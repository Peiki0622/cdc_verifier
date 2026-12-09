module v_bus_gray_counter4 (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_a_n,
    input  logic       rst_b_n,
    input  logic       inc_a,
    input  logic [3:0] alt_in,
    input  logic       local_en,
    output logic [3:0] bin_out,
    output logic       dbg_q
);
    logic [3:0] bin_q, gray_q, alt_a;
    logic [3:0] bin_n, gray_n;

    assign bin_n  = bin_q + {3'd0, inc_a};
    assign gray_n = bin_n ^ (bin_n >> 1); //@mut site=gray_enc id=ptr dst=gray_n bin=bin_n

    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            bin_q  <= 4'd0;
            gray_q <= 4'd0;
            alt_a  <= 4'd0;
        end else begin
            bin_q  <= bin_n;
            gray_q <= gray_n;
            alt_a  <= alt_in;
        end
    end

    logic [3:0] gray_sync1, gray_sync2;
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) gray_sync1 <= 4'd0;
        else          gray_sync1 <= gray_q; //@mut site=sync_s1 id=ptr dst=gray_sync1 src=gray_q alt=alt_a sel=alt_a[0]
    end

    always_ff @(posedge clk_b or negedge rst_b_n) begin //@mut site=s2_edge id=ptr clk=clk_b
        if (!rst_b_n) gray_sync2 <= 4'd0;
        else          gray_sync2 <= gray_sync1; //@mut site=sync_s2 id=ptr dst=gray_sync2 s1=gray_sync1 src=gray_q
    end

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) dbg_q <= 1'b0;
        else          dbg_q <= local_en; //@mut site=s1_fanout id=ptr dst=dbg_q s1=gray_sync1[0] local=local_en
    end

    assign bin_out[3] = gray_sync2[3];
    assign bin_out[2] = gray_sync2[3] ^ gray_sync2[2];
    assign bin_out[1] = bin_out[2] ^ gray_sync2[1];
    assign bin_out[0] = bin_out[1] ^ gray_sync2[0];
endmodule
