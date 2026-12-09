module v_bus_mcp_enable (
    input  logic        clk_a,
    input  logic        clk_b,
    input  logic        rst_a_n,
    input  logic        rst_b_n,
    input  logic        send_a,
    input  logic        alt_in,
    input  logic [31:0] data_in,
    input  logic        local_en,
    output logic [31:0] data_out,
    output logic        valid_out
);
    logic [31:0] data_a;
    logic        tog_a, alt_a;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            data_a <= 32'd0;
            tog_a  <= 1'b0;
            alt_a  <= 1'b0;
        end else begin
            alt_a <= alt_in;
            if (send_a) begin
                data_a <= data_in;
                tog_a  <= ~tog_a;
            end
        end
    end

    logic tog_sync1, tog_sync2, tog_dly;
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) tog_sync1 <= 1'b0;
        else          tog_sync1 <= tog_a; //@mut site=sync_s1 id=load dst=tog_sync1 src=tog_a alt=alt_a sel=alt_a
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin //@mut site=s2_edge id=load clk=clk_b
        if (!rst_b_n) tog_sync2 <= 1'b0;
        else          tog_sync2 <= tog_sync1; //@mut site=sync_s2 id=load dst=tog_sync2 s1=tog_sync1 src=tog_a mask=local_en en=alt_a
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) tog_dly <= 1'b0;
        else          tog_dly <= tog_sync2;
    end

    wire load_en = tog_sync2 ^ tog_dly;
    logic [31:0] data_b;
    logic        valid_b;

    //@mut-begin site=bus_raw_sync id=data dst_clk=clk_b dst_rst=rst_b_n src=data_a dst=data_b width=32
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) data_b <= 32'd0;
        else if (load_en) data_b <= data_a; //@mut site=qual_bypass id=data dst=data_b src=data_a
    end
    //@mut-end

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) valid_b <= 1'b0;
        else          valid_b <= load_en & local_en;
    end

    assign data_out  = data_b;
    assign valid_out = valid_b;
endmodule
