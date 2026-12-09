module v_bus_gray_counter8_param #(
    parameter int W = 4
) (
    input  logic         clk_a,
    input  logic         clk_b,
    input  logic         rst_n,
    input  logic         inc_a,
    output logic [W-1:0] gray_out
);
    logic [W-1:0] bin_q, gray_q;
    wire  [W-1:0] bin_n  = bin_q + {{(W-1){1'b0}}, inc_a};
    wire  [W-1:0] gray_n = bin_n ^ (bin_n >> 1);

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            bin_q  <= '0;
            gray_q <= '0;
        end else begin
            bin_q  <= bin_n;
            gray_q <= gray_n;
        end
    end

    logic [W-1:0] sync1, sync2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            sync1 <= '0;
            sync2 <= '0;
        end else begin
            sync1 <= gray_q;
            sync2 <= sync1;
        end
    end
    assign gray_out = sync2;
endmodule
