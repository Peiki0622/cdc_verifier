module b_dyn_mcp_short_hold (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       send_a,
    input  logic [7:0] data_in,
    output logic [7:0] data_out,
    output logic       valid_out
);
    logic [7:0] data_a;
    logic       tog_a;
    logic [3:0] hold_cnt;

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            data_a   <= 8'd0;
            tog_a    <= 1'b0;
            hold_cnt <= 4'd0;
        end else if (hold_cnt != 4'd0) begin
            hold_cnt <= hold_cnt - 4'd1;
        end else if (send_a) begin
            data_a   <= data_in;
            tog_a    <= ~tog_a;
            // Holds for only 1 fast clk_a cycle while clk_b is ~2.8x slower.
            hold_cnt <= 4'd1;
        end
    end

    logic tog_s1, tog_s2, tog_dly;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            tog_s1  <= 1'b0;
            tog_s2  <= 1'b0;
            tog_dly <= 1'b0;
        end else begin
            tog_s1  <= tog_a;
            tog_s2  <= tog_s1;
            tog_dly <= tog_s2;
        end
    end

    wire load_en = tog_s2 ^ tog_dly;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            data_out  <= 8'd0;
            valid_out <= 1'b0;
        end else begin
            if (load_en) data_out <= data_a;
            valid_out <= load_en;
        end
    end
endmodule
